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
use tracing::span::{Attributes, Id};
use tracing::{Event, Instrument, Level, Subscriber};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::{Layer, Registry};

const SPAN: &str = "collected_by_the_test";

#[derive(Clone, Debug)]
struct Line {
    level: Level,
    target: &'static str,
    /// Every field with its value, the message too, and then those of the spans
    /// around it.
    text: String,
    /// The SQL, if the driver wrote the line.
    statement: Option<String>,
}

/// The lines of one [`logged`] call.
#[derive(Debug)]
pub struct Log(Vec<Line>);

impl Log {
    /// The lines of `am.events` that name this event.
    pub fn events(&self, name: &str) -> Vec<&str> {
        let events = self.0.iter().filter(|line| line.target == "am.events");
        let texts = events.map(|line| line.text.as_str());
        texts
            .filter(|text| text.contains(&format!("\"{name}\"")))
            .collect()
    }

    /// The lines with this target.
    pub fn lines_of(&self, target: &str) -> Vec<&str> {
        let lines = self.0.iter().filter(|line| line.target == target);
        lines.map(|line| line.text.as_str()).collect()
    }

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

    /// The lines with the level `WARN`, without those of the driver.
    pub fn warnings(&self) -> Vec<&str> {
        let lines = self.0.iter().filter(|line| line.statement.is_none());
        let warnings = lines.filter(|line| line.level == Level::WARN);
        warnings.map(|line| line.text.as_str()).collect()
    }

    /// Whether any line has this text, those of the driver too.
    pub fn contains(&self, text: &str) -> bool {
        self.0.iter().any(|line| line.text.contains(text))
    }
}

/// Collect from now on. [`logged`] does this itself. A test that has a whole
/// process with background work calls it before the process starts.
///
/// `tracing` asks once for each kind of line whether a collector wants it, and
/// remembers the answer. A line that is written where there is no collector
/// answers "no" for the whole process, and every later statement would be
/// missing. That can be in a thread that is faster than this function, or in a
/// task of another test: a write takes the collector of its caller along, and
/// that is none if it began before this one was installed. So the question is
/// repeated each time.
pub fn listen() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let collector = Registry::default().with(Collector);
        tracing::subscriber::set_global_default(collector).expect("no other subscriber");
    });
    tracing::callsite::rebuild_interest_cache();
}

/// Run `work`, and return its result with everything that was logged for it.
pub async fn logged<T>(work: impl Future<Output = T>) -> (T, Log) {
    let collected = Collected::new();
    let result = collected.of(work).await;
    (result, collected.log())
}

/// As [`logged`], for a test that looks at the lines while something still runs
/// in the background.
pub struct Collected {
    lines: Lines,
    span: tracing::Span,
}

impl Collected {
    pub fn new() -> Self {
        listen();
        let lines = Lines::default();
        let span = tracing::error_span!(SPAN);
        span.with_subscriber(|(id, dispatch)| {
            let registry = dispatch.downcast_ref::<Registry>().expect("the registry");
            let span = registry.span(id).expect("the span");
            span.extensions_mut().insert(lines.clone());
        });
        Self { lines, span }
    }

    pub async fn of<T>(&self, work: impl Future<Output = T>) -> T {
        work.instrument(self.span.clone()).await
    }

    /// Start `work` in the background.
    pub fn spawn<T: Send + 'static>(
        &self,
        work: impl Future<Output = T> + Send + 'static,
    ) -> tokio::task::JoinHandle<T> {
        tokio::spawn(work.instrument(self.span.clone()))
    }

    /// The lines so far.
    pub fn log(&self) -> Log {
        Log(self.lines.0.lock().unwrap().clone())
    }

    /// Wait for the first line about this event.
    ///
    /// # Panics
    ///
    /// If there is none within 20 seconds.
    pub async fn until_event(&self, name: &str) {
        let written = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while self.log().events(name).is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        });
        let written = written.await;
        written.unwrap_or_else(|_elapsed| panic!("no line about `{name}`"));
    }
}

#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<Line>>>);

struct Collector;

/// The fields of a span.
struct Of(String);

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for Collector {
    fn on_new_span(&self, attributes: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let mut fields = Fields::default();
        attributes.record(&mut fields);
        let span = ctx.span(id).expect("the new span");
        span.extensions_mut().insert(Of(fields.text));
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let mut scope = ctx.event_scope(event).into_iter().flatten();
        let lines = scope.find_map(|span| span.extensions().get::<Lines>().cloned());
        let Some(Lines(lines)) = lines else { return };
        let mut fields = Fields::default();
        event.record(&mut fields);
        for span in ctx.event_scope(event).into_iter().flatten() {
            if let Some(Of(around)) = span.extensions().get() {
                fields.text.push_str(around);
            }
        }
        let of_the_driver = event.metadata().target() == "sqlx::query";
        let statement = of_the_driver.then(|| fields.sql());
        lines.lock().unwrap().push(Line {
            level: *event.metadata().level(),
            target: event.metadata().target(),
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
