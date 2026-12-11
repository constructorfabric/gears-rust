//! What the document parsers share: one [`FileParserBackend`] built from a
//! [`DocumentFormat`], and the helpers around their blocking read.

use std::future::Future;
use std::marker::PhantomData;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use bytes::Bytes;
use tokio::sync::Semaphore;

use crate::domain::error::DomainError;
use crate::domain::ir::{DocumentBuilder, ParsedBlock, ParsedDocument, ParsedSource};
use crate::domain::parser::FileParserBackend;

use super::bounded_read::read_bounded;
use super::limits::ParseLimits;

/// What one document format adds to a [`DocumentParser`]: its id, its
/// extensions and how to read a whole document.
pub trait DocumentFormat: Send + Sync + 'static {
    /// Parser id reported by `/info`.
    const ID: &'static str;
    const EXTENSIONS: &'static [&'static str];

    /// Reads `bytes`. `content_type` is the caller's hint; only HTML uses it
    /// (for the charset).
    fn read(
        bytes: Bytes,
        content_type: Option<String>,
        limits: ParseLimits,
    ) -> impl Future<Output = Result<ReadDocument, DomainError>> + Send;
}

/// A document as a format reads it.
pub struct ReadDocument {
    pub content_type: &'static str,
    pub title: Option<String>,
    pub language: Option<String>,
    pub blocks: Vec<ParsedBlock>,
}

impl ReadDocument {
    #[must_use]
    pub fn new(
        content_type: &'static str,
        title: Option<String>,
        blocks: Vec<ParsedBlock>,
    ) -> Self {
        Self {
            content_type,
            title,
            language: None,
            blocks,
        }
    }
}

/// The parser for format `F`: reads local files up to a size cap and
/// uploads, under [`ParseLimits`].
pub struct DocumentParser<F> {
    max_bytes: u64,
    limits: ParseLimits,
    // `fn() -> F`: the parser holds no `F`, so it is `Send + Sync` for any.
    format: PhantomData<fn() -> F>,
}

impl<F: DocumentFormat> DocumentParser<F> {
    #[must_use]
    pub fn new() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_BYTES,
            limits: ParseLimits::default(),
            format: PhantomData,
        }
    }

    /// Caps how much of a local file is read into memory.
    #[must_use]
    pub fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Replaces the default [`ParseLimits`].
    #[must_use]
    pub fn with_limits(mut self, limits: ParseLimits) -> Self {
        self.limits = limits;
        self
    }

    async fn parse(
        &self,
        bytes: Bytes,
        content_type: Option<&str>,
        source: ParsedSource,
        filename: Option<&str>,
    ) -> Result<ParsedDocument, DomainError> {
        let read = F::read(bytes, content_type.map(str::to_owned), self.limits.clone()).await?;
        let mut builder = document(
            source,
            read.content_type,
            read.blocks,
            read.title.as_deref(),
            filename,
        );
        if let Some(language) = read.language {
            builder = builder.language(language);
        }
        Ok(builder.build())
    }
}

impl<F: DocumentFormat> Default for DocumentParser<F> {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl<F: DocumentFormat> FileParserBackend for DocumentParser<F> {
    fn id(&self) -> &'static str {
        F::ID
    }

    fn supported_extensions(&self) -> &'static [&'static str] {
        F::EXTENSIONS
    }

    async fn parse_local_path(
        &self,
        path: &Path,
        resolved_content_type: Option<&str>,
    ) -> Result<ParsedDocument, DomainError> {
        let bytes = read_bounded(path, self.max_bytes).await?;
        let (source, filename) = local_source(path);
        self.parse(Bytes::from(bytes), resolved_content_type, source, filename)
            .await
    }

    async fn parse_bytes(
        &self,
        filename_hint: Option<&str>,
        content_type: Option<&str>,
        bytes: Bytes,
    ) -> Result<ParsedDocument, DomainError> {
        let source = uploaded_source(filename_hint);
        self.parse(bytes, content_type, source, filename_hint).await
    }
}

/// One mebibyte.
pub const MIB: u64 = 1024 * 1024;

/// Default of `FileParserConfig::max_file_size_mb`.
pub const DEFAULT_MAX_MB: u64 = 100;

/// Ceiling on how much of a local file a parser reads into memory by default;
/// `Gear::init` passes the configured value.
pub const DEFAULT_MAX_BYTES: u64 = DEFAULT_MAX_MB * MIB;

/// Default of `FileParserConfig::max_concurrent_reads`.
pub const DEFAULT_MAX_CONCURRENT_READS: usize = 64;

/// Slots for document reads on the blocking pool, shared by all parsers,
/// with the number they were created with.
static READ_SLOTS: OnceLock<(usize, Arc<Semaphore>)> = OnceLock::new();

/// Sets how many document reads may be queued or running on the blocking
/// pool at once, before the first read. The slots are process-wide and keep
/// the number they started with, so a second, different value is refused
/// (and logged) rather than applied halfway.
pub fn configure_concurrent_reads(max: usize) {
    let (current, _) = READ_SLOTS.get_or_init(|| (max, Arc::new(Semaphore::new(max))));
    if *current != max {
        tracing::warn!(
            requested = max,
            current,
            "document read slots are already set for this process; keeping them"
        );
    }
}

fn read_slots() -> &'static Arc<Semaphore> {
    let (_, slots) = READ_SLOTS.get_or_init(|| {
        (
            DEFAULT_MAX_CONCURRENT_READS,
            Arc::new(Semaphore::new(DEFAULT_MAX_CONCURRENT_READS)),
        )
    });
    slots
}

/// Runs `read` on the blocking pool inside the caller's tracing span. A
/// panic in `read` is our bug, not the document's: it is logged and reported
/// as an internal error without the panic text.
///
/// Each read holds one of the process-wide read slots until `read` returns,
/// also after the request that started it has gone; with every slot taken,
/// the read is refused as busy. Tokio cannot stop a blocking task, so a
/// timed-out request otherwise leaves its read, and the bytes it holds,
/// behind on the pool with nothing to count it.
// cancel-safe: dropping the future discards the result, but the read runs to
// the end on the blocking pool, holding its slot; `ParseLimits` bounds the
// work it can do, not the time it takes.
pub async fn run_blocking<T, F>(format: &'static str, read: F) -> Result<T, DomainError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, DomainError> + Send + 'static,
{
    run_blocking_in(read_slots(), format, read).await
}

async fn run_blocking_in<T, F>(
    slots: &Arc<Semaphore>,
    format: &'static str,
    read: F,
) -> Result<T, DomainError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, DomainError> + Send + 'static,
{
    let slot = Arc::clone(slots).try_acquire_owned().map_err(|_| {
        tracing::warn!(format, "every document read slot is taken; refusing");
        DomainError::busy("too many documents are being read; retry later")
    })?;
    let span = tracing::Span::current();
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        span.in_scope(read)
    })
    .await
    .map_err(|e| {
        // Not the error itself: its text carries the panic message, which can
        // quote the document.
        tracing::error!(
            format,
            panicked = e.is_panic(),
            cancelled = e.is_cancelled(),
            "parser task failed"
        );
        DomainError::internal(format!("{format} parser task failed"))
    })?
}

/// Source and file name of a local file.
fn local_source(path: &Path) -> (ParsedSource, Option<&str>) {
    (
        ParsedSource::LocalPath(path.display().to_string()),
        path.file_name().and_then(|s| s.to_str()),
    )
}

/// Source of an upload.
fn uploaded_source(filename_hint: Option<&str>) -> ParsedSource {
    ParsedSource::Uploaded {
        original_name: filename_hint.unwrap_or("unknown").to_owned(),
    }
}

/// A document builder with what every parser sets: content type, blocks,
/// the document's own title or else the file name, and the file name.
fn document(
    source: ParsedSource,
    content_type: &str,
    blocks: Vec<ParsedBlock>,
    title: Option<&str>,
    filename: Option<&str>,
) -> DocumentBuilder {
    let mut builder = DocumentBuilder::new(source)
        .content_type(content_type)
        .blocks(blocks);
    if let Some(title) = title.or(filename) {
        builder = builder.title(title);
    }
    if let Some(filename) = filename {
        builder = builder.original_filename(filename);
    }
    builder
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_abandoned_read_keeps_its_slot_until_it_returns() {
        let slots = Arc::new(Semaphore::new(1));
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (started_tx, started) = tokio::sync::oneshot::channel::<()>();
        let first = run_blocking_in(&slots, "TEST", move || {
            started_tx.send(()).expect("the test waits for the start");
            wait.recv().expect("the test releases the read");
            Ok(())
        });
        // The request gives up once the read has started; the read goes on.
        let abandoned = tokio::time::timeout(std::time::Duration::from_millis(50), async {
            tokio::join!(first, started).0
        })
        .await;
        assert!(abandoned.is_err(), "the read is still running");

        let refused = run_blocking_in(&slots, "TEST", || Ok(()))
            .await
            .expect_err("no slot is free");
        assert!(matches!(refused, DomainError::Busy { .. }), "{refused:?}");

        release.send(()).unwrap();
        let free = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if slots.available_permits() == 1 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(free.is_ok(), "the slot comes back when the read returns");
        assert!(run_blocking_in(&slots, "TEST", || Ok(())).await.is_ok());
    }

    #[tokio::test]
    async fn a_panicking_parser_is_an_internal_error_without_the_panic_text() {
        let err = run_blocking("TEST", || -> Result<(), DomainError> {
            panic!("secret detail");
        })
        .await
        .expect_err("the task panicked");
        assert!(matches!(err, DomainError::Internal { .. }), "{err:?}");
        assert!(!err.to_string().contains("secret detail"), "{err}");
    }
}
