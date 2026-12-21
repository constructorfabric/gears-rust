//! Evidence for a failing scenario: the logs of every process, printed once.

use std::any::Any;
use std::io::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::task::Poll;

use anyhow::Result;

/// The payload of a panic caught by [`catch_panics`]; resume it with
/// [`std::panic::resume_unwind`].
pub type PanicPayload = Box<dyn Any + Send>;

/// Polls `scenario` to completion and returns its output, or the payload of a
/// panic raised while polling it.
///
/// The future is dropped before this returns, so the caller can read the
/// process logs (which the scenario may have borrowed mutably) and then resume
/// the panic.
pub async fn catch_panics<F: Future>(scenario: F) -> Result<F::Output, PanicPayload> {
    let mut running = std::pin::pin!(scenario);
    std::future::poll_fn(|cx| {
        // Holds because a panicked scenario is dropped unpolled and only the
        // log files are read afterwards.
        match catch_unwind(AssertUnwindSafe(|| running.as_mut().poll(cx))) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(result)) => Poll::Ready(Ok(result)),
            Err(payload) => Poll::Ready(Err(payload)),
        }
    })
    .await
}

/// Renders named process logs as one report. A log that could not be read, or
/// was withheld because it carried a secret, becomes a one-line notice.
#[must_use]
pub fn render_logs<'a>(logs: impl IntoIterator<Item = (&'a str, Result<String>)>) -> String {
    logs.into_iter()
        .map(|(name, log)| match log {
            Ok(log) => format!("{name} log:\n{log}"),
            Err(error) => format!("{name} log withheld: {error}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Writes `report` to `out`. A write error is reported on stderr and not
/// returned, so the scenario's own failure always reaches the caller.
#[allow(unknown_lints, de1301_no_print_macros)] // the failure report goes to the test runner's captured stderr
pub fn print_report(out: &mut impl Write, report: &str) {
    if let Err(error) = writeln!(out, "{report}") {
        eprintln!("failure logs not written: {error}");
    }
}
