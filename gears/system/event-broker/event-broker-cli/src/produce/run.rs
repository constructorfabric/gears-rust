//! The `eventctl produce` run: resolve, build, publish, report; the pipe form
//! reads stdin one event body per line.

use std::path::Path;
use std::pin::pin;
use std::sync::Arc;

use event_broker_sdk::Ack;
use event_broker_sdk::EventBrokerApi;
use event_broker_sdk::EventBrokerError;
use event_broker_sdk::EventV1;
use event_broker_sdk::IngestOutcome;
use event_broker_sdk::rest::RestBroker;
use serde::Serialize;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use toolkit_security::SecurityContext;

use crate::cli::GlobalArgs;
use crate::context::{ContextResolver, Environment, Flags, ReadCappedError, read_capped};
use crate::exit::{BrokerFailure, CliError, StderrLine, StdoutWriteError};
use crate::produce::batcher::{Batch, Batcher, NumberedEvent};
use crate::produce::event_input::{EventDefaults, EventInput, InputError, ProduceScope};
use crate::produce::line_reader::{LineItem, LineReader, MAX_LINE_BYTES};
use crate::produce::type_directory::TypeDirectory;
use crate::signals::{Signal, Signals};
use crate::transport::CallLog;

/// How a produce run ended: with the failure to report, or ended by a signal
/// whose code the run exits with.
#[derive(Debug)]
pub enum ProduceEnd {
    /// The run failed; `main` writes the error line and exits by its code.
    Failed(CliError),
    /// The run was ended by `signal`; it exits 128 plus the signal's number.
    Signalled(Signal),
}

/// How the publish request ended: with the broker's answer, or abandoned by a
/// second signal.
enum Sent {
    Answered(Result<IngestOutcome, BrokerFailure>),
    Abandoned(Signal),
}

/// The line a second signal leaves on stderr: the request was abandoned, so
/// whether the broker stored the event is unknown.
const UNKNOWN_OUTCOME: &str = "the event's outcome is unknown; re-running may store it twice";

/// One JSON line on stdout: the event's id and the outcome the broker's
/// answer names.
#[derive(Debug, Serialize)]
struct ResultLine {
    id: uuid::Uuid,
    outcome: &'static str,
}

/// One JSON line on stdout for an event read from a pipe line: the line, the
/// event's id and the outcome the broker's answer names.
#[derive(Debug, Serialize)]
struct EventResultLine {
    line: u64,
    id: uuid::Uuid,
    outcome: &'static str,
}

/// Runs one `produce`: without `--data`, the pipe form reads stdin one event
/// body per line; with it, the single form builds the event from the body,
/// publishes it stateless, and writes one result line.
///
/// Everything before a request and every result write is raced against the
/// signal stream, since none of it holds server state; a signal there ends
/// the run at once. A publish keeps the first-signal-finishes rule: the first
/// signal lets the request in flight finish, a second one abandons it.
///
/// # Errors
///
/// [`ProduceEnd::Failed`] when a setting is missing or invalid, the body file
/// cannot be read, a body is refused, the broker refuses a publish or cannot
/// be reached, or an output line cannot be written;
/// [`ProduceEnd::Signalled`] when a signal ends the run.
pub async fn run(
    global: &GlobalArgs,
    args: &crate::cli::ProduceArgs,
    env: Environment,
    signals: &mut Signals,
) -> Result<(), ProduceEnd> {
    if args.data.is_none() {
        return pipe_run(global, args, env, signals).await;
    }
    let prepared = tokio::select! {
        biased;
        signal = signals.recv() => return Err(ProduceEnd::Signalled(signal)),
        // The single form's prepare is synchronous, so a signal during it is
        // seen when it returns; the pipe form resolves before its own loop
        // and races its type reads there.
        prepared = async { prepare(global, args, env) } => prepared,
    };
    let (log, broker, ctx, event) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => return Err(ProduceEnd::Failed(error)),
    };
    let mut publish = pin!(log.call("publish", broker.publish(&ctx, &event, Ack::Accepted)));
    let mut interrupted: Option<Signal> = None;
    let sent = loop {
        tokio::select! {
            biased;
            answered = &mut publish => break Sent::Answered(answered),
            signal = signals.recv() => {
                // The first signal lets the request finish; a second one
                // stops waiting.
                if interrupted.is_some() {
                    break Sent::Abandoned(signal);
                }
                interrupted = Some(signal);
            }
        }
    };
    match sent {
        Sent::Abandoned(signal) => {
            StderrLine::new(&UNKNOWN_OUTCOME).write();
            Err(ProduceEnd::Signalled(signal))
        }
        Sent::Answered(Err(failure)) => {
            // The broker answered before the run ended, so the outcome is
            // known: the refusal is reported, and the signal's code wins.
            if let Some(signal) = interrupted {
                StderrLine::new(&failure).write();
                return Err(ProduceEnd::Signalled(signal));
            }
            Err(ProduceEnd::Failed(CliError::Broker(failure)))
        }
        Sent::Answered(Ok(outcome)) => {
            let line = render(&event, outcome).map_err(ProduceEnd::Failed)?;
            // The write holds no server state, so a signal during it ends the
            // run at once.
            let written = tokio::select! {
                biased;
                signal = signals.recv() => return Err(ProduceEnd::Signalled(signal)),
                written = write_line(&line) => written,
            };
            written.map_err(ProduceEnd::Failed)?;
            match interrupted {
                Some(signal) => Err(ProduceEnd::Signalled(signal)),
                None => Ok(()),
            }
        }
    }
}

/// Resolves the context, reads the body and builds the event: everything the
/// publish needs, none of it holding server state.
///
/// # Errors
///
/// [`CliError`] when a setting is missing or invalid, the `--data` body is
/// missing or its `@FILE` cannot be read, the body is refused, or the
/// security context cannot be built.
fn prepare(
    global: &GlobalArgs,
    args: &crate::cli::ProduceArgs,
    env: Environment,
) -> Result<(CallLog, RestBroker, SecurityContext, EventV1), CliError> {
    let context = ContextResolver::new(env).resolve(&flags_of(global))?;
    let body = event_body(args)?;
    let defaults = EventDefaults {
        subject_tenant: args.tenant.unwrap_or_else(|| context.identity().tenant()),
        subject_owner: context.identity().subject(),
        scope: args.scope.unwrap_or(ProduceScope::AsGiven),
    };
    let event = EventInput::parse(&body)?.into_event(&defaults)?;
    let (broker, ctx, log) = connect(&context, global.debug)?;
    Ok((log, broker, ctx, event))
}

/// The resolve flags of a produce run.
fn flags_of(global: &GlobalArgs) -> Flags {
    Flags {
        broker: global.broker.clone(),
        registry: global.registry.clone(),
        output: global.output,
        config: global.config.clone(),
        context: global.context.clone(),
    }
}

/// Connects to the resolved broker and builds the security context the
/// publishes send with.
///
/// # Errors
///
/// [`CliError`] when the broker endpoint is invalid or the security context
/// cannot be built.
fn connect(
    context: &crate::context::ResolvedContext,
    debug: bool,
) -> Result<(RestBroker, SecurityContext, CallLog), CliError> {
    let broker = context.broker().connect()?;
    let ctx = context
        .identity()
        .security_context(context.credential().bearer())?;
    let log = CallLog::new(debug, context.broker());
    Ok((broker, ctx, log))
}

/// The event body: the `--data` value, or the contents of the file an
/// `@FILE` value names, capped like every local read.
///
/// # Errors
///
/// [`CliError::Usage`] when no `--data` was given, or the file cannot be read
/// or is over the cap.
fn event_body(args: &crate::cli::ProduceArgs) -> Result<String, CliError> {
    let Some(data) = &args.data else {
        return Err(CliError::Usage(
            "no event: pass --data with an inline body or @FILE".to_owned(),
        ));
    };
    let Some(path) = data.strip_prefix('@') else {
        return Ok(data.clone());
    };
    read_capped(Path::new(path)).map_err(|error| match error {
        ReadCappedError::Io(error) => CliError::Usage(format!(
            "cannot read the event body file {path}: {}",
            error.kind()
        )),
        ReadCappedError::TooLarge => CliError::Usage(format!(
            "the event body file {path} is larger than the 1 MiB cap"
        )),
    })
}

/// The result line: the event's id and the outcome word the broker's answer
/// names.
///
/// # Errors
///
/// [`CliError::Render`] when the line does not serialize, which no two-field
/// struct does: a broken internal invariant.
fn render(event: &EventV1, outcome: IngestOutcome) -> Result<String, CliError> {
    let line = ResultLine {
        id: event.id(),
        outcome: outcome_word(outcome),
    };
    let rendered = serde_json::to_string(&line).map_err(CliError::Render)?;
    Ok(format!("{rendered}\n"))
}

/// The outcome word the result line carries.
fn outcome_word(outcome: IngestOutcome) -> &'static str {
    match outcome {
        IngestOutcome::Accepted => "accepted",
        IngestOutcome::Persisted => "persisted",
        IngestOutcome::Duplicate => "duplicate",
    }
}

/// Writes one line to stdout and flushes it: a reader that stopped reading
/// ends the run through the existing closed-stdout rule.
///
/// # Errors
///
/// [`CliError::Output`] when the write or the flush fails.
async fn write_line(line: &str) -> Result<(), CliError> {
    let mut stdout = tokio::io::stdout();
    write_to(&mut stdout, line).await
}

/// Writes one line to `out` and flushes it.
///
/// # Errors
///
/// [`CliError::Output`] when the write or the flush fails.
async fn write_to<W: AsyncWrite + Unpin>(out: &mut W, line: &str) -> Result<(), CliError> {
    out.write_all(line.as_bytes())
        .await
        .map_err(StdoutWriteError::new)?;
    out.flush().await.map_err(StdoutWriteError::new)?;
    Ok(())
}

/// What one pipe run publishes with: the broker, its call log, the security
/// context and the defaults the bodies' absent members are filled from.
struct PipePublish {
    log: CallLog,
    broker: Arc<dyn EventBrokerApi>,
    ctx: SecurityContext,
    defaults: EventDefaults,
}

/// An inclusive range of pipe lines, as the stderr lines name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LineRange {
    first: u64,
    last: u64,
}

/// The stand-in deadline of the linger arm while no batch is open: the arm
/// is disabled then, so the instant is never polled.
const NO_LINGER: std::time::Duration = std::time::Duration::from_hours(24);

/// How the pipe form ended, with the line ranges its stderr lines name.
#[derive(Debug)]
enum PipeEnd {
    /// Every batch went out and every result line was written.
    Done,
    /// A local failure after the open batch went out: the error line is the
    /// failure's own.
    Failed(CliError),
    /// Ended by `signal` while no request was in flight; `unsent` names the
    /// lines read and never sent.
    Interrupted {
        /// The signal that ended the run.
        signal: Signal,
        /// The lines read and never sent, when there are any.
        unsent: Option<LineRange>,
    },
    /// The batch in flight was abandoned by a second signal: `sent` names its
    /// lines, `unsent` the lines read after it.
    Abandoned {
        /// The signal that stopped the wait.
        signal: Signal,
        /// The lines of the abandoned batch.
        sent: LineRange,
        /// The lines read after the batch, never sent, when there are any.
        unsent: Option<LineRange>,
    },
    /// The broker refused a batch whole; nothing of `range` is stored. A
    /// first signal that arrived beside the refusal ends the run by its code.
    BatchRefused {
        /// The lines of the refused batch.
        range: LineRange,
        /// The broker's refusal.
        failure: BrokerFailure,
        /// The first signal, when one arrived beside the refusal.
        signal: Option<Signal>,
        /// The local error the run ended over instead, when the refusal of
        /// the open batch ended it: its line is written under the refusal's,
        /// so an input or read error is not lost to the refusal. Boxed, so
        /// the end stays under the `result_large_err` bound.
        dropped: Option<Box<CliError>>,
    },
}

impl PipeEnd {
    /// Carries the local error `dropped` beside a refusal that ended the run
    /// over it: the read or input error a refusal would otherwise drop, and
    /// which [`finish_pipe`] writes under the refusal's line. Any other end
    /// is kept as it is.
    fn with_dropped(self, dropped: PipeEnd) -> Self {
        match (self, dropped) {
            (
                Self::BatchRefused {
                    range,
                    failure,
                    signal,
                    ..
                },
                Self::Failed(error),
            ) => Self::BatchRefused {
                range,
                failure,
                signal,
                dropped: Some(Box::new(error)),
            },
            (end, _) => end,
        }
    }
}

/// Runs the pipe form: resolves the context, then reads stdin one line at a
/// time, builds each event, resolves its type once, and publishes the
/// batches the batcher cuts, one request at a time.
///
/// # Errors
///
/// [`ProduceEnd`] as [`finish_pipe`] maps the loop's end, its stderr lines
/// written on the way.
async fn pipe_run(
    global: &GlobalArgs,
    args: &crate::cli::ProduceArgs,
    env: Environment,
    signals: &mut Signals,
) -> Result<(), ProduceEnd> {
    let context = match ContextResolver::new(env).resolve(&flags_of(global)) {
        Ok(context) => context,
        Err(error) => return Err(ProduceEnd::Failed(error.into())),
    };
    let (broker, ctx, log) = match connect(&context, global.debug) {
        Ok(joined) => joined,
        Err(error) => return Err(ProduceEnd::Failed(error)),
    };
    let publish = PipePublish {
        log,
        broker: Arc::new(broker),
        ctx,
        defaults: EventDefaults {
            subject_tenant: args.tenant.unwrap_or_else(|| context.identity().tenant()),
            subject_owner: context.identity().subject(),
            scope: args.scope.unwrap_or(ProduceScope::AsGiven),
        },
    };
    let mut stdout = tokio::io::stdout();
    finish_pipe(pipe_loop(tokio::io::stdin(), &mut stdout, publish, signals).await)
}

/// Runs the pipe form from the reader's items to the run's end: one reader
/// task posts numbered lines into the capacity-1 mailbox, the loop parses,
/// builds, resolves and batches them, and every batch goes out one request
/// at a time.
///
/// The loop is one `select!`, biased: the signal stream first, then a line,
/// then the open batch's linger deadline, which is off while no batch is
/// open. The line work before a publish holds no server state, so it is
/// raced against the signal stream; only the publish in flight keeps the
/// first-signal-finishes rule.
///
/// # Errors
///
/// [`PipeEnd`] with the end the run leaves.
async fn pipe_loop<R, W>(reader: R, out: W, publish: PipePublish, signals: &mut Signals) -> PipeEnd
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
{
    let (mailbox, mut items) = mpsc::channel(1);
    let reader_task = tokio::spawn(LineReader::new(reader, mailbox).run());
    let directory = TypeDirectory::new(publish.broker.clone());
    let mut looped = PipeLoop {
        publish,
        directory,
        batcher: Batcher::new(),
        open_lines: Vec::new(),
        out,
    };
    looped.run(&mut items, reader_task, signals).await
}

/// The pipe loop's state: what the publishes send with, the type directory,
/// the batcher, and the lines of its open batch.
struct PipeLoop<W: AsyncWrite + Unpin> {
    publish: PipePublish,
    directory: TypeDirectory,
    batcher: Batcher,
    /// The lines of the open batch's events, in push order: the batch's
    /// result lines name them, and an interrupt names the ones never sent.
    /// The batcher does not carry per-event lines, so the loop mirrors them.
    open_lines: Vec<u64>,
    out: W,
}

impl<W: AsyncWrite + Unpin> PipeLoop<W> {
    /// The select loop, to the run's end: the signal stream first, then a
    /// line, then the open batch's linger deadline, which is off while no
    /// batch is open.
    async fn run(
        &mut self,
        items: &mut mpsc::Receiver<LineItem>,
        reader: tokio::task::JoinHandle<std::io::Result<()>>,
        signals: &mut Signals,
    ) -> PipeEnd {
        loop {
            let deadline = self.batcher.deadline();
            tokio::select! {
                biased;
                signal = signals.recv() => {
                    break PipeEnd::Interrupted { signal, unsent: self.unsent() };
                }
                item = items.recv() => {
                    let Some(item) = item else {
                        break self.reader_ended(reader, signals).await;
                    };
                    if let Err(end) = self.line(item, signals).await {
                        break end;
                    }
                }
                () = tokio::time::sleep_until(
                    deadline.unwrap_or_else(|| tokio::time::Instant::now() + NO_LINGER),
                ), if deadline.is_some() => {
                    if let Err(end) = self.send_open(signals).await {
                        break end;
                    }
                }
            }
        }
    }

    /// The line arm: accepts one item raced against the signal stream, and
    /// reports the batch its push closed. A refused line ends the run, and
    /// the open batch goes out before it.
    ///
    /// # Errors
    ///
    /// [`PipeEnd`] when the line or its batch ended the run.
    async fn line(&mut self, item: LineItem, signals: &mut Signals) -> Result<(), PipeEnd> {
        // The unsent range is a snapshot: the only await below is the type
        // read, which changes nothing but the directory, and a push appends
        // `line` itself, so the snapshot's range still covers everything
        // unsent.
        let unsent = self.unsent_through(item_line(&item));
        let accepted = tokio::select! {
            biased;
            signal = signals.recv() => {
                return Err(PipeEnd::Interrupted {
                    signal,
                    unsent: Some(unsent),
                });
            }
            accepted = self.accept(item) => accepted,
        };
        match accepted {
            Err(end) => {
                // The open batch goes out before the run ends on the
                // refusal; a refusal or an abandon of that send ends the run
                // instead, and a refusal that ends it over `end` keeps
                // `end`'s line beside it.
                match self.send_open(signals).await {
                    Ok(()) => Err(end),
                    Err(refusal) => Err(refusal.with_dropped(end)),
                }
            }
            Ok(Some(batch)) => {
                let lines = self.drain_lines(batch.events().len());
                self.send_and_report(batch, lines, signals).await
            }
            Ok(None) => Ok(()),
        }
    }

    /// The reader's end decides the exit: a clean end is EOF; a failed read
    /// or a panicked reader never reads as one. The open batch goes out
    /// first, so every line read before the end is sent.
    async fn reader_ended(
        &mut self,
        reader: tokio::task::JoinHandle<std::io::Result<()>>,
        signals: &mut Signals,
    ) -> PipeEnd {
        let failed = match reader.await {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(format!("the read from stdin failed ({})", error.kind())),
            Err(_) => Some("the reader reading stdin failed".to_owned()),
        };
        let ended = match failed {
            Some(detail) => PipeEnd::Failed(CliError::Reader(detail)),
            None => PipeEnd::Done,
        };
        // The open batch goes out first, so every line read before the end
        // is sent; a refusal that ends the run over the read failure keeps
        // the read failure's line beside it.
        if let Err(end) = self.send_open(signals).await {
            return end.with_dropped(ended);
        }
        ended
    }

    /// Parses, builds, resolves and pushes one mailbox item; the batch this
    /// push closed comes back. Holds no server state: the only await is the
    /// type read, which the caller races against the signal stream. A
    /// refused line ends the run, and the caller sends the open batch first.
    ///
    /// # Errors
    ///
    /// [`PipeEnd::Failed`] when the line is refused, or the type read failed.
    async fn accept(&mut self, item: LineItem) -> Result<Option<Batch>, PipeEnd> {
        let (line, text) = match item {
            LineItem::Line { number, text } => (number, text),
            LineItem::TooLong { number } => {
                return Err(PipeEnd::Failed(CliError::Input(InputError::LineTooLong {
                    line: number,
                    max: MAX_LINE_BYTES,
                })));
            }
            LineItem::NotUtf8 { number } => {
                return Err(PipeEnd::Failed(CliError::Input(InputError::LineNotUtf8 {
                    line: number,
                })));
            }
            LineItem::ReadFailed { number } => {
                return Err(PipeEnd::Failed(CliError::Reader(format!(
                    "line {number}: the read from stdin failed"
                ))));
            }
        };
        let input = EventInput::parse(&text).map_err(|refusal| refused(line, refusal))?;
        let event = input
            .into_event(&self.publish.defaults)
            .map_err(|refusal| refused(line, refusal))?;
        let key = self
            .directory
            .batch_key(&self.publish.ctx, event.event_type())
            .await
            .map_err(refused_call)?;
        let closed = self.batcher.push(key, NumberedEvent { line, event });
        self.open_lines.push(line);
        // The closed batch's lines leave the mirror where the batch is
        // reported: the caller drains them for its result lines.
        Ok(closed)
    }

    /// Sends the open batch, if any: the linger deadline, a closed cut and
    /// the run's end all ask for it here. `Err` ends the run.
    ///
    /// # Errors
    ///
    /// [`PipeEnd`] when the send ended the run.
    async fn send_open(&mut self, signals: &mut Signals) -> Result<(), PipeEnd> {
        let Some(batch) = self.batcher.flush() else {
            return Ok(());
        };
        let lines = std::mem::take(&mut self.open_lines);
        self.send_and_report(batch, lines, signals).await
    }

    /// Sends one batch and reports it: the result lines on stdout when the
    /// broker answered and no signal waits, the refused range on stderr when
    /// the broker refused the batch whole. `Err` ends the run.
    ///
    /// # Errors
    ///
    /// [`PipeEnd`] when the send or its report ended the run.
    async fn send_and_report(
        &mut self,
        batch: Batch,
        lines: Vec<u64>,
        signals: &mut Signals,
    ) -> Result<(), PipeEnd> {
        let sent_range = LineRange {
            first: batch.first_line(),
            last: batch.last_line(),
        };
        let (sent, first) = self.send(&batch, signals).await;
        match sent {
            Sent::Abandoned(signal) => Err(PipeEnd::Abandoned {
                signal,
                sent: sent_range,
                unsent: self.unsent(),
            }),
            Sent::Answered(Err(failure)) => Err(PipeEnd::BatchRefused {
                range: sent_range,
                failure,
                signal: first,
                dropped: None,
            }),
            Sent::Answered(Ok(outcome)) => {
                // A signal that arrived while the request ran ends the run
                // before any result line: the report write could block on a
                // stalled stdout reader and hold the exit past the signal.
                // What the unsent line names is the batcher's open lines.
                if let Some(signal) = first {
                    return Err(PipeEnd::Interrupted {
                        signal,
                        unsent: self.unsent(),
                    });
                }
                self.report(&batch, &lines, outcome, signals).await?;
                Ok(())
            }
        }
    }

    /// Sends one batch: one request in flight, the first signal lets the
    /// request finish, a second one stops waiting. The first signal, when
    /// one arrived, comes back beside the answer.
    async fn send(&self, batch: &Batch, signals: &mut Signals) -> (Sent, Option<Signal>) {
        let mut publish = pin!(
            self.publish.log.call(
                "publish_batch",
                self.publish
                    .broker
                    .publish_batch(&self.publish.ctx, batch.events(), Ack::Accepted),
            )
        );
        let mut first: Option<Signal> = None;
        let sent = loop {
            tokio::select! {
                biased;
                answered = &mut publish => break Sent::Answered(answered),
                signal = signals.recv() => {
                    // The first signal lets the request finish; a second one
                    // stops waiting.
                    if first.is_some() {
                        break Sent::Abandoned(signal);
                    }
                    first = Some(signal);
                }
            }
        };
        (sent, first)
    }

    /// Writes one result line per event of the batch, each write raced
    /// against the signal stream: a write holds no server state, so a signal
    /// during it ends the run at once.
    ///
    /// # Errors
    ///
    /// [`PipeEnd`] when a render or a write failed, or a signal ended the
    /// run.
    async fn report(
        &mut self,
        batch: &Batch,
        lines: &[u64],
        outcome: IngestOutcome,
        signals: &mut Signals,
    ) -> Result<(), PipeEnd> {
        // The unsent range is a snapshot: nothing is pushed while the
        // results are written.
        let unsent = self.unsent();
        let outcome = outcome_word(outcome);
        for (event, line) in batch.events().iter().zip(lines) {
            let rendered = render_event(*line, event.id(), outcome).map_err(PipeEnd::Failed)?;
            let written = tokio::select! {
                biased;
                signal = signals.recv() => {
                    return Err(PipeEnd::Interrupted { signal, unsent });
                }
                written = write_to(&mut self.out, &rendered) => written,
            };
            written.map_err(PipeEnd::Failed)?;
        }
        Ok(())
    }

    /// The range of lines read and never sent: the open batch's. `None` when
    /// everything read was sent.
    fn unsent(&self) -> Option<LineRange> {
        let first = *self.open_lines.first()?;
        let last = *self.open_lines.last()?;
        Some(LineRange { first, last })
    }

    /// [`PipeLoop::unsent`] extended through `line`: the range while `line`
    /// was read but not yet built or pushed.
    fn unsent_through(&self, line: u64) -> LineRange {
        match self.unsent() {
            Some(range) => LineRange {
                first: range.first,
                last: range.last.max(line),
            },
            None => LineRange {
                first: line,
                last: line,
            },
        }
    }

    /// Takes the line numbers of the `count` events a closed batch carries,
    /// in push order.
    fn drain_lines(&mut self, count: usize) -> Vec<u64> {
        self.open_lines.drain(..count).collect()
    }
}

/// The line a mailbox item came from.
fn item_line(item: &LineItem) -> u64 {
    match item {
        LineItem::Line { number, .. }
        | LineItem::TooLong { number }
        | LineItem::NotUtf8 { number }
        | LineItem::ReadFailed { number } => *number,
    }
}

/// The run-ending failure for a refused line: the line and the rule, and the
/// line to re-run from.
fn refused(line: u64, refusal: InputError) -> PipeEnd {
    PipeEnd::Failed(CliError::Input(InputError::LineRefused {
        line,
        refusal: Box::new(refusal),
    }))
}

/// The run-ending failure for a refused broker call: the category's exit
/// code and line.
fn refused_call(error: event_broker_sdk::EventBrokerError) -> PipeEnd {
    PipeEnd::Failed(CliError::Broker(BrokerFailure::from(error)))
}

/// Maps the pipe end to the stderr lines it leaves and the `ProduceEnd` the
/// binary's dispatch exits by.
fn finish_pipe(end: PipeEnd) -> Result<(), ProduceEnd> {
    match end {
        PipeEnd::Done => Ok(()),
        PipeEnd::Failed(error) => Err(ProduceEnd::Failed(error)),
        PipeEnd::Interrupted { signal, unsent } => {
            if let Some(range) = unsent {
                StderrLine::new(&format_args!(
                    "lines {}-{} were read and not sent; re-run from line {}",
                    range.first, range.last, range.first
                ))
                .write();
            }
            Err(ProduceEnd::Signalled(signal))
        }
        PipeEnd::Abandoned {
            signal,
            sent,
            unsent,
        } => {
            let line = match unsent {
                Some(range) => format!(
                    "lines {}-{} were sent and their outcome is unknown; \
                     lines {}-{} were read and not sent; \
                     re-run from line {} (lines {}-{} may then be stored twice)",
                    sent.first,
                    sent.last,
                    range.first,
                    range.last,
                    sent.first,
                    sent.first,
                    sent.last
                ),
                None => format!(
                    "lines {}-{} were sent and their outcome is unknown; \
                     re-run from line {} (lines {}-{} may then be stored twice)",
                    sent.first, sent.last, sent.first, sent.first, sent.last
                ),
            };
            StderrLine::new(&line).write();
            Err(ProduceEnd::Signalled(signal))
        }
        PipeEnd::BatchRefused {
            range,
            failure,
            signal,
            dropped,
        } => {
            if matches!(failure.error(), EventBrokerError::Transport(_)) {
                // The request was sent and nothing answered, so the broker
                // may have stored the batch: the outcome is unknown, the
                // same word an abandoned request leaves.
                StderrLine::new(&format_args!(
                    "lines {}-{} were sent and their outcome is unknown; \
                     re-run from line {} (lines {}-{} may then be stored twice)",
                    range.first, range.last, range.first, range.first, range.last
                ))
                .write();
            } else {
                StderrLine::new(&format_args!(
                    "lines {}-{} were refused by the broker and are not stored; \
                     re-run from line {}",
                    range.first, range.last, range.first
                ))
                .write();
            }
            if let Some(error) = &dropped {
                StderrLine::new(error).write();
            }
            match signal {
                // The refusal is the run's last word, and the signal's code
                // wins over it.
                Some(signal) => {
                    StderrLine::new(&failure).write();
                    Err(ProduceEnd::Signalled(signal))
                }
                None => Err(ProduceEnd::Failed(CliError::Broker(failure))),
            }
        }
    }
}

/// The result line of one event read from `line`.
///
/// # Errors
///
/// [`CliError::Render`] when the line does not serialize, which no
/// three-field struct does: a broken internal invariant.
fn render_event(line: u64, id: uuid::Uuid, outcome: &'static str) -> Result<String, CliError> {
    let rendered =
        serde_json::to_string(&EventResultLine { line, id, outcome }).map_err(CliError::Render)?;
    Ok(format!("{rendered}\n"))
}

#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;
