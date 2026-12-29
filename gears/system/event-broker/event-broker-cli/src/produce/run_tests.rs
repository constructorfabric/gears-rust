//! The pipe `produce` loop: what one reader's items make it send, write and
//! end with, driven against the broker double and a test reader.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use event_broker_sdk::GtsTypeId;
use event_broker_sdk::IngestOutcome;
use event_broker_sdk::api::EventBrokerApi;
use tokio::io::{AsyncRead, ReadBuf};
use tokio::sync::{Mutex, oneshot};
use tokio::time::timeout;

use super::{LineRange, PipeEnd, PipePublish, ProduceEnd, finish_pipe, pipe_loop};
use crate::exit::ExitCode;
use crate::produce::batcher::Batcher;
use crate::produce::event_input::{EventDefaults, ProduceScope};
use crate::produce::type_directory::tests::{AnsweringBroker, BatchAnswer, registered_page};
use crate::signals::{Signal, Signals};
use crate::transport::{BrokerEndpoint, CallLog};
use toolkit_security::SecurityContext;

/// The bound every awaited step in these tests keeps: a loop that never ends
/// fails the test instead of hanging it.
const BOUND: Duration = Duration::from_secs(5);

/// The tenant the bodies' absent `subject_tenant` is filled with.
const TENANT: &str = "00000000-0000-0000-0000-000000000002";
/// The subject an absent `subject_owner` would be filled with.
const SUBJECT: &str = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";

/// The first line the tests feed: a valid body with a fixed id.
const LINE_1: &str = concat!(
    r#"{"type":"gts.cf.core.events.event.v1~example.reports.report.requested.v1~","#,
    r#""subject":"r-1","subject_type":"gts.example.finance.report.subject.v1~","#,
    r#""id":"0193abcd-0000-7000-8000-000000000001"}"#
);
/// The second line the tests feed: a valid body with the next fixed id.
const LINE_2: &str = concat!(
    r#"{"type":"gts.cf.core.events.event.v1~example.reports.report.requested.v1~","#,
    r#""subject":"r-2","subject_type":"gts.example.finance.report.subject.v1~","#,
    r#""id":"0193abcd-0000-7000-8000-000000000002"}"#
);

/// The pipe tests' turnstile: a signal sent to our own pid reaches every
/// registered stream in this process, so the tests that run the loop one at
/// a time keep a stray signal from ending a neighbour's loop.
static PIPE_TESTS: Mutex<()> = Mutex::const_new(());

/// How [`LineSource`] ends once its bytes are spent.
enum End {
    /// End of input.
    Eof,
    /// The read fails.
    Fail,
    /// The read panics: a reader task that dies mid-gather.
    Panic,
    /// The read never ends: an input that stays open and idle.
    #[cfg(unix)]
    Pending,
}

/// A test reader: yields its bytes once, then ends, fails, panics or stays
/// pending as [`End`] says.
struct LineSource {
    bytes: Vec<u8>,
    end: End,
}

impl LineSource {
    /// A source that yields `lines` and then ends as `end` says.
    fn of(lines: &str, end: End) -> Self {
        Self {
            bytes: lines.as_bytes().to_vec(),
            end,
        }
    }
}

impl AsyncRead for LineSource {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        if this.bytes.is_empty() {
            return match this.end {
                End::Eof => Poll::Ready(Ok(())),
                End::Fail => Poll::Ready(Err(std::io::Error::other("the read failed"))),
                End::Panic => panic!("the read exploded"),
                #[cfg(unix)]
                End::Pending => Poll::Pending,
            };
        }
        let take = buf.remaining().min(this.bytes.len());
        let yielded: Vec<u8> = this.bytes.drain(..take).collect();
        buf.put_slice(&yielded);
        Poll::Ready(Ok(()))
    }
}

/// The pipe loop's dependencies: the double, an anonymous context and the
/// defaults the bodies' absent members are filled from.
fn publish_of(broker: Arc<dyn EventBrokerApi>) -> PipePublish {
    let endpoint = match BrokerEndpoint::parse("http://127.0.0.1:1") {
        Ok(endpoint) => endpoint,
        Err(error) => panic!("the test broker url does not parse: {error}"),
    };
    PipePublish {
        log: CallLog::new(false, &endpoint),
        broker,
        ctx: SecurityContext::anonymous(),
        defaults: EventDefaults {
            subject_tenant: TENANT.parse().expect("a fixed uuid"),
            subject_owner: SUBJECT.parse().expect("a fixed uuid"),
            scope: ProduceScope::AsGiven,
        },
    }
}

/// Installs the signal handlers: the loop races them, so the tests need them.
fn signals() -> Signals {
    match Signals::install() {
        Ok(signals) => signals,
        Err(error) => panic!("the signal handlers did not install: {error}"),
    }
}

/// The result lines a two-line batch answered `accepted` leaves: the fixed
/// ids, one compact JSON object per line.
fn two_accepted_lines() -> String {
    concat!(
        r#"{"line":1,"id":"0193abcd-0000-7000-8000-000000000001","outcome":"accepted"}"#,
        "\n",
        r#"{"line":2,"id":"0193abcd-0000-7000-8000-000000000002","outcome":"accepted"}"#,
        "\n",
    )
    .to_owned()
}

/// The pipe body's head: the type member, one line under the width bound.
const LINE_HEAD: &str =
    r#"{"type":"gts.cf.core.events.event.v1~example.reports.report.requested.v1~","#;
/// The pipe body's tail: the subject type member and the closing brace.
const LINE_TAIL: &str = r#""subject_type":"gts.example.finance.report.subject.v1~"}"#;

/// The `n`th pipe line: a valid body whose id the builder mints.
fn line_n(n: u64) -> String {
    format!("{LINE_HEAD}\"subject\":\"r-{n}\",{LINE_TAIL}")
}

/// The gap between the kill and the gate's release: signal delivery is
/// sub-millisecond, and the gap keeps the kill ahead of the release, so the
/// signal is what the in-flight publish's wait sees first.
const SIGNAL_GAP: Duration = Duration::from_millis(500);

/// The first line the unresolved-row test feeds: a valid body whose type the
/// double answers no page for, so the line resolves `Unresolved` (D21).
const UNRESOLVED_LINE: &str = concat!(
    r#"{"type":"gts.cf.core.events.event.v1~example.reports.report.withdrawn.v1~","#,
    r#""subject":"r-1","subject_type":"gts.example.finance.report.subject.v1~","#,
    r#""id":"0193abcd-0000-7000-8000-000000000001"}"#
);
/// The type of the second line of the unresolved-row test: the type the
/// double's registered page names (`LINE_2`'s).
const LINE_TYPE: &str = "gts.cf.core.events.event.v1~example.reports.report.requested.v1~";

/// The `GtsTypeId` the by-id double's page map is keyed on.
fn line_type_id(text: &str) -> GtsTypeId {
    let Ok(id) = GtsTypeId::try_new(text) else {
        panic!("{text} is not a GTS type id");
    };
    id
}

#[tokio::test]
async fn eof_flushes_the_open_batch_and_exits_0() {
    let _turn = PIPE_TESTS.lock().await;
    let broker = Arc::new(AnsweringBroker::for_pipe(
        registered_page(),
        BatchAnswer::Outcome(IngestOutcome::Accepted),
    ));
    let api: Arc<dyn EventBrokerApi> = broker.clone();
    let mut out = Vec::new();
    let mut signals = signals();

    let end = pipe_loop(
        LineSource::of(&format!("{LINE_1}\n{LINE_2}\n"), End::Eof),
        &mut out,
        publish_of(api),
        &mut signals,
    )
    .await;

    // One batch of the two lines, sent once; the run ended clean.
    let PipeEnd::Done = end else {
        panic!("EOF did not end the run clean: {end:?}");
    };
    assert_eq!(broker.batch_events(), vec![2]);
    assert_eq!(
        String::from_utf8(out).expect("utf-8 results"),
        two_accepted_lines()
    );
}

#[tokio::test]
async fn per_event_lines_carry_the_batch_outcome() {
    let _turn = PIPE_TESTS.lock().await;
    let broker = Arc::new(AnsweringBroker::for_pipe(
        registered_page(),
        BatchAnswer::Outcome(IngestOutcome::Accepted),
    ));
    let api: Arc<dyn EventBrokerApi> = broker.clone();
    let mut out = Vec::new();
    let mut signals = signals();

    let end = pipe_loop(
        LineSource::of(&format!("{LINE_1}\n{LINE_2}\n"), End::Eof),
        &mut out,
        publish_of(api),
        &mut signals,
    )
    .await;

    let PipeEnd::Done = end else {
        panic!("the answered batch did not end the run clean: {end:?}");
    };
    // One compact JSON line per event, in line order, each with the batch's
    // outcome and the event's own id.
    assert_eq!(
        String::from_utf8(out).expect("utf-8 results"),
        two_accepted_lines()
    );
}

#[tokio::test]
async fn a_read_failure_exits_1_after_the_open_batch_is_sent() {
    let _turn = PIPE_TESTS.lock().await;
    let broker = Arc::new(AnsweringBroker::for_pipe(
        registered_page(),
        BatchAnswer::Outcome(IngestOutcome::Accepted),
    ));
    let api: Arc<dyn EventBrokerApi> = broker.clone();
    let mut out = Vec::new();
    let mut signals = signals();

    let end = pipe_loop(
        LineSource::of(&format!("{LINE_1}\n{LINE_2}\n"), End::Fail),
        &mut out,
        publish_of(api),
        &mut signals,
    )
    .await;

    // The open batch (lines 1-2) went out before the run ended; the failure
    // names the line the read failed on, which the reader never posted.
    assert_eq!(broker.batch_events(), vec![2]);
    let PipeEnd::Failed(error) = end else {
        panic!("a read failure did not fail the run: {end:?}");
    };
    assert_eq!(error.exit_code(), ExitCode::FAILURE);
    assert!(
        error.to_string().contains("line 3"),
        "the failing line is named: {error}"
    );
}

#[tokio::test]
async fn a_panicked_reader_exits_1_after_the_open_batch() {
    let _turn = PIPE_TESTS.lock().await;
    let broker = Arc::new(AnsweringBroker::for_pipe(
        registered_page(),
        BatchAnswer::Outcome(IngestOutcome::Accepted),
    ));
    let api: Arc<dyn EventBrokerApi> = broker.clone();
    let mut out = Vec::new();
    let mut signals = signals();

    let end = pipe_loop(
        LineSource::of(&format!("{LINE_1}\n"), End::Panic),
        &mut out,
        publish_of(api),
        &mut signals,
    )
    .await;

    // A panicked reader never reads as EOF: the open batch went out and the
    // run ended exit 1, not 0.
    assert_eq!(broker.batch_events(), vec![1]);
    let PipeEnd::Failed(error) = end else {
        panic!("a panicked reader did not fail the run: {end:?}");
    };
    assert_eq!(error.exit_code(), ExitCode::FAILURE);
    assert_eq!(error.to_string(), "the reader reading stdin failed");
}

#[tokio::test]
async fn a_read_failure_before_a_refused_batch_keeps_the_read_failures_line() {
    let _turn = PIPE_TESTS.lock().await;
    let broker = Arc::new(AnsweringBroker::for_pipe(
        registered_page(),
        BatchAnswer::Refused,
    ));
    let api: Arc<dyn EventBrokerApi> = broker.clone();
    let mut out = Vec::new();
    let mut signals = signals();

    let end = pipe_loop(
        LineSource::of(&format!("{LINE_1}\n{LINE_2}\n"), End::Fail),
        &mut out,
        publish_of(api),
        &mut signals,
    )
    .await;

    // The read failure ends the line path after the open batch went out,
    // and the batch's refusal ends the run over it: the refusal names its
    // range and keeps the read failure's line beside it, and the refusal's
    // own exit code stands.
    assert_eq!(broker.batch_events(), vec![2]);
    let PipeEnd::BatchRefused {
        range,
        ref dropped,
        signal,
        ..
    } = end
    else {
        panic!("the refused batch did not end the run: {end:?}");
    };
    assert_eq!(range, LineRange { first: 1, last: 2 });
    assert_eq!(signal, None);
    let Some(error) = dropped else {
        panic!("the read failure's line is kept beside the refusal: {end:?}");
    };
    assert_eq!(error.to_string(), "line 3: the read from stdin failed");
    let Err(ProduceEnd::Failed(failure)) = finish_pipe(end) else {
        panic!("the refusal did not fail the run");
    };
    assert_eq!(failure.exit_code(), ExitCode::PERMISSION_DENIED);
    assert_eq!(out, Vec::<u8>::new());
}

#[tokio::test]
async fn a_panicked_reader_before_a_refused_batch_keeps_the_read_failures_line() {
    let _turn = PIPE_TESTS.lock().await;
    let broker = Arc::new(AnsweringBroker::for_pipe(
        registered_page(),
        BatchAnswer::Refused,
    ));
    let api: Arc<dyn EventBrokerApi> = broker.clone();
    let mut out = Vec::new();
    let mut signals = signals();

    let end = pipe_loop(
        LineSource::of(&format!("{LINE_1}\n"), End::Panic),
        &mut out,
        publish_of(api),
        &mut signals,
    )
    .await;

    // The reader's panic ends the read path after the line was read, and
    // the open batch's refusal ends the run over it: the refusal keeps the
    // read failure's line beside it, and the refusal's own exit code stands.
    assert_eq!(broker.batch_events(), vec![1]);
    let PipeEnd::BatchRefused {
        range,
        ref dropped,
        signal,
        ..
    } = end
    else {
        panic!("the refused batch did not end the run: {end:?}");
    };
    assert_eq!(range, LineRange { first: 1, last: 1 });
    assert_eq!(signal, None);
    let Some(error) = dropped else {
        panic!("the read failure's line is kept beside the refusal: {end:?}");
    };
    assert_eq!(error.to_string(), "the reader reading stdin failed");
    let Err(ProduceEnd::Failed(failure)) = finish_pipe(end) else {
        panic!("the refusal did not fail the run");
    };
    assert_eq!(failure.exit_code(), ExitCode::PERMISSION_DENIED);
    assert_eq!(out, Vec::<u8>::new());
}

// The signal reaches the loop through this process's own pid: the kill runs
// while the loop's type read is parked on the double's pending answer, so the
// run can only end by the signal. Margin: the type read is observed first
// (bounded by BOUND), the kill lands after it, and the loop must end within
// BOUND of it; the pending read would otherwise hold the loop forever, so
// even a slow scheduler cannot pass the test by waiting the read out.
#[cfg(unix)]
#[tokio::test]
async fn an_interrupt_during_a_type_read_abandons_at_once() {
    let _turn = PIPE_TESTS.lock().await;
    let broker = Arc::new(
        AnsweringBroker::for_pipe(registered_page(), BatchAnswer::Pending).with_pending_types(),
    );
    let api: Arc<dyn EventBrokerApi> = broker.clone();
    let mut signals = signals();

    let looped = tokio::spawn(async move {
        let mut out = Vec::new();
        let end = pipe_loop(
            LineSource::of(&format!("{LINE_1}\n"), End::Eof),
            &mut out,
            publish_of(api),
            &mut signals,
        )
        .await;
        (end, out)
    });

    let Ok(()) = timeout(BOUND, async {
        while broker.type_calls() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    else {
        panic!("the type read did not start within the bound");
    };
    let sent = std::process::Command::new("kill")
        .args(["-INT", &std::process::id().to_string()])
        .status();
    let sent = match sent {
        Ok(sent) => sent,
        Err(error) => panic!("kill did not start: {error}"),
    };
    assert!(sent.success(), "kill failed");

    let Ok(joined) = timeout(BOUND, looped).await else {
        panic!("the loop did not end within the bound of the signal");
    };
    let Ok((end, out)) = joined else {
        panic!("the loop task panicked");
    };
    let PipeEnd::Interrupted { signal, unsent } = end else {
        panic!("a signal during the type read did not end the run: {end:?}");
    };
    // The type read is raced, not waited out: nothing was published, and the
    // interrupted line is the one read and not sent.
    assert_eq!(signal, Signal::Interrupt);
    assert_eq!(unsent, Some(LineRange { first: 1, last: 1 }));
    assert_eq!(broker.batch_events(), Vec::<usize>::new());
    assert_eq!(out, Vec::<u8>::new());
}

// The linger has no margin to lose: the clock is paused, and tokio does not
// advance a paused clock by itself while a blocking task runs, so the batch's
// deadline never comes. That task is also the test's bound, because a timeout
// on the paused clock would never fire. The double answers the type read
// without waiting, so the poll that makes the call also pushes line 1 and
// parks the loop in its select: once the call is seen, the batch is open.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn an_interrupt_while_an_open_batch_lingers_names_its_lines() {
    let _turn = PIPE_TESTS.lock().await;
    let (_ended, running) = std::sync::mpsc::channel::<()>();
    let mut bound = tokio::task::spawn_blocking(move || running.recv_timeout(BOUND));
    let broker = Arc::new(AnsweringBroker::for_pipe(
        registered_page(),
        BatchAnswer::Outcome(IngestOutcome::Accepted),
    ));
    let api: Arc<dyn EventBrokerApi> = broker.clone();
    let mut signals = signals();

    let looped = tokio::spawn(async move {
        let mut out = Vec::new();
        let end = pipe_loop(
            LineSource::of(&format!("{LINE_1}\n"), End::Pending),
            &mut out,
            publish_of(api),
            &mut signals,
        )
        .await;
        (end, out)
    });

    tokio::select! {
        () = async {
            while broker.type_calls() != 1 {
                tokio::task::yield_now().await;
            }
        } => {}
        _ = &mut bound => panic!("the type read did not start within the bound"),
    }
    let sent = std::process::Command::new("kill")
        .args(["-INT", &std::process::id().to_string()])
        .status();
    let Ok(sent) = sent else {
        panic!("kill did not start");
    };
    assert!(sent.success(), "kill failed");

    let joined = tokio::select! {
        joined = looped => joined,
        _ = &mut bound => panic!("the loop did not end within the bound"),
    };
    let Ok((end, out)) = joined else {
        panic!("the loop task panicked");
    };
    let PipeEnd::Interrupted { signal, unsent } = end else {
        panic!("a signal during the linger did not end the run: {end:?}");
    };
    assert_eq!(signal, Signal::Interrupt);
    assert_eq!(unsent, Some(LineRange { first: 1, last: 1 }));
    assert_eq!(broker.batch_events(), Vec::<usize>::new());
    assert_eq!(out, Vec::<u8>::new());
}

// Margin: the publish is held by the double's gate, so the kill always lands
// while the request is in flight; SIGNAL_GAP keeps the kill ahead of the
// release, and the loop must end within BOUND of the release. The
// `finish_pipe` call below writes the refusal's two stderr lines into the
// test's own output - that write is the behaviour the row pins.
#[cfg(unix)]
#[tokio::test]
async fn a_batch_refused_after_a_signal_writes_no_stdout() {
    let _turn = PIPE_TESTS.lock().await;
    let (release, hold) = oneshot::channel();
    let broker = Arc::new(
        AnsweringBroker::for_pipe(registered_page(), BatchAnswer::Refused)
            .with_held_first_batch(hold),
    );
    let api: Arc<dyn EventBrokerApi> = broker.clone();
    let mut signals = signals();

    let looped = tokio::spawn(async move {
        let mut out = Vec::new();
        let end = pipe_loop(
            LineSource::of(&format!("{LINE_1}\n{LINE_2}\n"), End::Eof),
            &mut out,
            publish_of(api),
            &mut signals,
        )
        .await;
        (end, out)
    });

    // The double records the call before it waits, so a non-empty count is
    // the publish in flight behind the gate.
    let Ok(()) = timeout(BOUND, async {
        while broker.batch_events() != vec![2] {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    else {
        panic!("the batch publish did not start within the bound");
    };
    let sent = std::process::Command::new("kill")
        .args(["-INT", &std::process::id().to_string()])
        .status();
    let Ok(sent) = sent else {
        panic!("kill did not start");
    };
    assert!(sent.success(), "kill failed");
    tokio::time::sleep(SIGNAL_GAP).await;
    let Ok(()) = release.send(()) else {
        panic!("the publish gate is gone");
    };

    let Ok(joined) = timeout(BOUND, looped).await else {
        panic!("the loop did not end within the bound of the signal");
    };
    let Ok((end, out)) = joined else {
        panic!("the loop task panicked");
    };

    // The refusal beside the signal: no result line on stdout, the refused
    // range named, and the signal's code wins over the refusal.
    assert!(
        matches!(
            end,
            PipeEnd::BatchRefused {
                range: LineRange { first: 1, last: 2 },
                signal: Some(_),
                ..
            }
        ),
        "a refused batch beside a signal did not end by the signal: {end:?}"
    );
    assert_eq!(out, Vec::<u8>::new());
    let ended = finish_pipe(end);
    let Err(ProduceEnd::Signalled(seen)) = ended else {
        panic!("the refused batch beside a signal did not end Signalled: {ended:?}");
    };
    assert_eq!(seen, Signal::Interrupt);
}

// Margin: the first batch's publish is held while the open second batch's
// linger deadline passes, so on the poll after the answer both the line arm
// and the deadline arm are ready at once; the loop must end within BOUND of
// the release.
#[tokio::test]
async fn a_ready_line_wins_over_a_ready_deadline() {
    let _turn = PIPE_TESTS.lock().await;
    let (release, hold) = oneshot::channel();
    let broker = Arc::new(
        AnsweringBroker::for_pipe(
            registered_page(),
            BatchAnswer::Outcome(IngestOutcome::Accepted),
        )
        .with_held_first_batch(hold),
    );
    let api: Arc<dyn EventBrokerApi> = broker.clone();
    let mut signals = signals();

    let mut lines = String::new();
    for n in 1..=102 {
        lines.push_str(&line_n(n));
        lines.push('\n');
    }
    let looped = tokio::spawn(async move {
        let mut out = Vec::new();
        let end = pipe_loop(
            LineSource::of(&lines, End::Eof),
            &mut out,
            publish_of(api),
            &mut signals,
        )
        .await;
        (end, out)
    });

    let Ok(()) = timeout(BOUND, async {
        while broker.batch_events() != vec![100] {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    else {
        panic!("the first batch's publish did not start within the bound");
    };
    // The open batch (line 101) outlives its linger deadline behind the gate.
    tokio::time::sleep(Batcher::LINGER + Duration::from_millis(150)).await;
    let Ok(()) = release.send(()) else {
        panic!("the publish gate is gone");
    };

    let Ok(joined) = timeout(BOUND, looped).await else {
        panic!("the loop did not end within the bound of the release");
    };
    let Ok((end, out)) = joined else {
        panic!("the loop task panicked");
    };

    let PipeEnd::Done = end else {
        panic!("the run did not end clean: {end:?}");
    };
    // The ready line joined the open batch before the passed deadline could
    // flush it: one batch of both events after EOF.
    assert_eq!(broker.batch_events(), vec![100, 2]);
    let text = String::from_utf8(out).expect("utf-8 results");
    let rows: Vec<&str> = text.lines().collect();
    assert_eq!(rows.len(), 102, "the result lines: {text}");
    for (index, row) in rows.iter().enumerate() {
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(row) else {
            panic!("the result line is not JSON: {row}");
        };
        assert_eq!(parsed["line"], (index + 1) as u64, "the result line: {row}");
        assert_eq!(parsed["outcome"], "accepted", "the result line: {row}");
        assert!(
            parsed["id"]
                .as_str()
                .is_some_and(|id| uuid::Uuid::try_parse(id).is_ok()),
            "the result line's id: {row}"
        );
    }
}

// D21's pipe table: an unresolved type is not the CLI's decision - the line
// goes out in its own batch and the broker's publish answer is the outcome -
// so a resolved line after an unresolved one must still run.
#[tokio::test]
async fn an_unresolved_type_row_does_not_stop_the_pipe() {
    let _turn = PIPE_TESTS.lock().await;
    let broker = Arc::new(
        AnsweringBroker::answering_by_id([(line_type_id(LINE_TYPE), registered_page())])
            .with_batch(BatchAnswer::Outcome(IngestOutcome::Accepted)),
    );
    let api: Arc<dyn EventBrokerApi> = broker.clone();
    let mut out = Vec::new();
    let mut signals = signals();

    let end = pipe_loop(
        LineSource::of(&format!("{UNRESOLVED_LINE}\n{LINE_2}\n"), End::Eof),
        &mut out,
        publish_of(api),
        &mut signals,
    )
    .await;

    // The run continued past the unresolved line: the second line's batch
    // went out beside the first's, one one-event batch each (the key change
    // cut the first), and both lines carry the publish answer's outcome.
    let PipeEnd::Done = end else {
        panic!("the unresolved row stopped the pipe: {end:?}");
    };
    assert_eq!(broker.batch_events(), vec![1, 1]);
    assert_eq!(
        String::from_utf8(out).expect("utf-8 results"),
        concat!(
            r#"{"line":1,"id":"0193abcd-0000-7000-8000-000000000001","outcome":"accepted"}"#,
            "\n",
            r#"{"line":2,"id":"0193abcd-0000-7000-8000-000000000002","outcome":"accepted"}"#,
            "\n",
        )
    );
}
