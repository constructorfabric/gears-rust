//! `WorkerBuilder::build()` warns when it replaces a zero backoff. The test
//! installs a global subscriber, so it has its own test binary.

use std::io;
use std::sync::{Arc, Mutex};

use tokio_util::sync::CancellationToken;

use toolkit_taskward::{
    BackoffConfig, Bulkhead, BulkheadConfig, ConcurrencyLimit, Directive, ErrorPolicy,
    WorkerAction, WorkerBuilder,
};

/// Collects what the subscriber writes.
#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|poisoned| io::Error::other(poisoned.to_string()))?
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct IdleAction;

impl WorkerAction for IdleAction {
    type Payload = ();
    type Error = String;

    async fn execute(&mut self, _cancel: &CancellationToken) -> Result<Directive, String> {
        Ok(Directive::idle())
    }
}

#[test]
fn build_warns_once_when_it_replaces_a_zero_backoff() {
    let log = LogBuffer::default();
    let writer = log.clone();
    tracing_subscriber::fmt()
        .without_time()
        .with_target(false)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .init();

    let _idle = WorkerBuilder::new("idle", CancellationToken::new())
        .on_error(ErrorPolicy::Idle)
        .build(IdleAction);
    let _backs_off = WorkerBuilder::new("backs-off", CancellationToken::new())
        .bulkhead(Bulkhead::new(
            "backs-off",
            BulkheadConfig {
                semaphore: ConcurrencyLimit::Unlimited,
                backoff: BackoffConfig::default(),
            },
        ))
        .on_error(ErrorPolicy::Retry)
        .build(IdleAction);
    let _sweeper = WorkerBuilder::new("sweeper", CancellationToken::new())
        .on_error(ErrorPolicy::Retry)
        .build(IdleAction);

    let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert_eq!(
        text,
        " WARN ErrorPolicy::Retry needs a backoff above zero, using the default backoff worker=sweeper\n"
    );
}
