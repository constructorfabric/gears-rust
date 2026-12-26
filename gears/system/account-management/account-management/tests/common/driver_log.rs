//! What a piece of code logs, and the statements that the database driver sends
//! for it.
//!
//! `SQLite` runs its statements on a thread of its own, so a subscriber of the
//! calling task would not see them. The driver takes the current span along,
//! and so everything inside of one span is collected here.
//!
//! The collector is the subscriber of the whole process. A test binary that uses
//! it cannot use `#[traced_test]`.

use std::fmt::{Debug, Write};
use std::sync::{Arc, Mutex, Once};

use tracing::field::{Field, Visit};
use tracing::{Event, Instrument, Level, Subscriber};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::{Layer, Registry};

const SPAN: &str = "collected_by_the_test";

#[derive(Clone, Debug)]
struct Line {
    level: Level,
    /// Every field with its value, the message too.
    text: String,
    /// The SQL, if the driver wrote the line.
    statement: Option<String>,
}

/// The lines of one [`logged`] call.
#[derive(Debug)]
pub struct Log(Vec<Line>);

impl Log {
    /// The SQL of every statement, in order. Without the ones that the pool sends
    /// to set up a new connection, which can happen at any time.
    pub fn statements(&self) -> Vec<&str> {
        let statements = self.0.iter().filter_map(|line| line.statement.as_deref());
        let of_the_pool = |sql: &str| sql.starts_with("PRAGMA ") || sql.starts_with("SET ");
        statements.filter(|sql| !of_the_pool(sql)).collect()
    }

    /// The lines with the level `ERROR`.
    pub fn errors(&self) -> Vec<&str> {
        let errors = self.0.iter().filter(|line| line.level == Level::ERROR);
        errors.map(|line| line.text.as_str()).collect()
    }

    /// Whether any line has this text, those of the driver too.
    pub fn contains(&self, text: &str) -> bool {
        self.0.iter().any(|line| line.text.contains(text))
    }
}

/// Run `work`, and return its result with everything that was logged for it.
pub async fn logged<T>(work: impl Future<Output = T>) -> (T, Log) {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let collector = Registry::default().with(Collector);
        tracing::subscriber::set_global_default(collector).expect("no other subscriber");
    });
    let lines = Lines::default();
    let span = tracing::error_span!(SPAN);
    span.with_subscriber(|(id, dispatch)| {
        let registry = dispatch.downcast_ref::<Registry>().expect("the registry");
        let span = registry.span(id).expect("the span");
        span.extensions_mut().insert(lines.clone());
    });
    let result = work.instrument(span).await;
    let lines = lines.0.lock().unwrap().clone();
    (result, Log(lines))
}

#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<Line>>>);

struct Collector;

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for Collector {
    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let mut scope = ctx.event_scope(event).into_iter().flatten();
        let lines = scope.find_map(|span| span.extensions().get::<Lines>().cloned());
        let Some(Lines(lines)) = lines else { return };
        let mut fields = Fields::default();
        event.record(&mut fields);
        let of_the_driver = event.metadata().target() == "sqlx::query";
        let statement = of_the_driver.then(|| fields.sql());
        lines.lock().unwrap().push(Line {
            level: *event.metadata().level(),
            text: fields.text,
            statement,
        });
    }
}

#[derive(Default)]
struct Fields {
    text: String,
    /// The first words of a statement, or all of a short one.
    summary: String,
    statement: String,
}

impl Fields {
    fn sql(&self) -> String {
        let sql = match self.statement.trim() {
            "" => &self.summary,
            sql => sql,
        };
        sql.to_owned()
    }
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "summary" => value.clone_into(&mut self.summary),
            "db.statement" => value.clone_into(&mut self.statement),
            _ => {}
        }
        self.record_debug(field, &value);
    }

    #[allow(clippy::use_debug, reason = "a field has no other form")]
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        write!(self.text, "{field}={value:?} ").expect("a string");
    }
}
