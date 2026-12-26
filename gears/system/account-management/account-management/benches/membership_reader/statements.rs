//! The statements that a call sends, and how long they took.
//!
//! The driver logs every statement with its time. `tests/common/driver_log.rs`
//! collects those lines as text. That is too slow for a measurement, so this
//! collector only adds up numbers.

use std::cell::Cell;
use std::fmt::Debug;
use std::time::Duration;

use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::{Layer, Registry};

const DRIVER: &str = "sqlx::query";

#[derive(Clone, Copy, Debug, Default)]
pub struct Statements {
    pub count: u32,
    /// From the moment at which a statement gets its connection until its last
    /// row is there.
    pub time: Duration,
}

tokio::task_local! {
    static SENT: Cell<Statements>;
}

/// Run `call`, and return its result with the statements that it sent.
/// [`listen`] must have been called.
pub async fn counted<T>(call: impl Future<Output = T>) -> (T, Statements) {
    let work = async {
        let result = call.await;
        (result, SENT.with(Cell::get))
    };
    SENT.scope(Cell::default(), work).await
}

/// Listen to the driver from now on, and print every other warning. Only the
/// first call in a process does something.
pub fn listen() {
    let driver = Targets::new().with_target(DRIVER, LevelFilter::DEBUG);
    let others = Targets::new()
        .with_default(LevelFilter::WARN)
        .with_target(DRIVER, LevelFilter::OFF);
    let warnings = tracing_subscriber::fmt::layer().with_writer(std::io::stderr);
    let layers = Registry::default()
        .with(Driver.with_filter(driver))
        .with(warnings.with_filter(others));
    // An error means that somebody listens already. If that is not `Driver`,
    // every read seems to send no statement, and the first check ends the run.
    tracing::subscriber::set_global_default(layers).ok();
}

struct Driver;

impl<S: Subscriber> Layer<S> for Driver {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        // The driver logs in the task of the call. Other tasks do not count.
        SENT.try_with(|sent| {
            let mut elapsed = Elapsed(0.0);
            event.record(&mut elapsed);
            let Statements { count, time } = sent.get();
            sent.set(Statements {
                count: count + 1,
                time: time + Duration::from_secs_f64(elapsed.0),
            });
        })
        .ok();
    }
}

struct Elapsed(f64);

impl Visit for Elapsed {
    fn record_f64(&mut self, field: &Field, value: f64) {
        if field.name() == "elapsed_secs" {
            self.0 = value;
        }
    }

    fn record_debug(&mut self, _: &Field, _: &dyn Debug) {}
}
